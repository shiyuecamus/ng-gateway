//! The complete source sample exchanged through a borrowed C record.

use super::abi::{
    self, NgByteSlice, NgPointPatch, NgPointSample, NgSampleClockQuality, NgSampleOrigin,
    NgSampleRawQuality, NgSampleSourceQuality, NgSampleUtc, NgScalarValue,
    NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
    ingress::{PointPatch, SourceTimeUpdate, SourceTimestamp},
};

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, RetainedBacking, SampleOrigin,
        SampleUpdateKind, SourceQuality, TimeQuality,
    },
    value::NGValue,
};
use std::{alloc::Layout, slice, str, sync::Arc};

#[cfg(test)]
#[path = "../../../tests/unit/ffi/native_point_sample.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/ffi/native_point_patch.rs"]
mod patch_tests;

macro_rules! sample_tags {
    ($model:ty, $encode:ident, $decode:ident; $($variant:path => $tag:path),+ $(,)?) => {
        fn $encode(value: $model) -> u8 {
            match value { $($variant => $tag,)+ }
        }

        fn $decode(tag: u8) -> Result<$model, u32> {
            match tag {
                $($tag => Ok($variant),)+
                _ => Err(NG_STATUS_INVALID_BUFFER),
            }
        }
    };
}

sample_tags!(Freshness, freshness_tag, freshness;
    Freshness::Unknown => abi::NG_SAMPLE_FRESHNESS_UNKNOWN,
    Freshness::Current => abi::NG_SAMPLE_FRESHNESS_CURRENT,
    Freshness::Recovering => abi::NG_SAMPLE_FRESHNESS_RECOVERING,
    Freshness::Stale => abi::NG_SAMPLE_FRESHNESS_STALE,
);
sample_tags!(SampleUpdateKind, update_tag, update;
    SampleUpdateKind::Observation => abi::NG_SAMPLE_OBSERVATION,
    SampleUpdateKind::Freshness => abi::NG_SAMPLE_FRESHNESS_UPDATE,
    SampleUpdateKind::SourceGap => abi::NG_SAMPLE_SOURCE_GAP,
);
sample_tags!(SourceTimeStatus, source_time_tag, source_time_status;
    SourceTimeStatus::NotObserved => abi::NG_SAMPLE_TIME_NOT_OBSERVED,
    SourceTimeStatus::NotProvided => abi::NG_SAMPLE_TIME_NOT_PROVIDED,
    SourceTimeStatus::NotBound => abi::NG_SAMPLE_TIME_NOT_BOUND,
    SourceTimeStatus::Partial => abi::NG_SAMPLE_TIME_PARTIAL,
    SourceTimeStatus::Uninterpreted => abi::NG_SAMPLE_TIME_UNINTERPRETED,
    SourceTimeStatus::Invalid => abi::NG_SAMPLE_TIME_INVALID,
    SourceTimeStatus::Provided => abi::NG_SAMPLE_TIME_PROVIDED,
);
sample_tags!(ProtocolTimeKind, protocol_tag, protocol_kind;
    ProtocolTimeKind::UpstreamServer => abi::NG_SAMPLE_PROTOCOL_TIME_UPSTREAM,
    ProtocolTimeKind::ReportCreated => abi::NG_SAMPLE_PROTOCOL_TIME_REPORT,
    ProtocolTimeKind::DatasetStateChanged => abi::NG_SAMPLE_PROTOCOL_TIME_DATASET,
);
sample_tags!(QualityValidity, quality_tag, quality;
    QualityValidity::Unknown => abi::NG_SAMPLE_QUALITY_UNKNOWN,
    QualityValidity::Good => abi::NG_SAMPLE_QUALITY_GOOD,
    QualityValidity::Questionable => abi::NG_SAMPLE_QUALITY_QUESTIONABLE,
    QualityValidity::Invalid => abi::NG_SAMPLE_QUALITY_INVALID,
);

impl NgPointSample {
    /// Lend one complete source sample. Its dynamic fields stay with the original caller.
    pub fn borrow(sample: &PointSample) -> Result<Self, u32> {
        let value_type = sample.value.as_ref().map(|value| value.data_type());
        if value_type != sample.value_type {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let value = borrow_optional_value(sample.value.as_ref());
        let protocol_time = sample.protocol_time;
        Ok(Self {
            point_id: sample.point_id,
            freshness: freshness_tag(sample.freshness),
            update_kind: update_tag(sample.update_kind),
            source_time_status: source_time_tag(sample.source_time_status),
            protocol_time_kind: protocol_time
                .map_or(abi::NG_SAMPLE_PROTOCOL_TIME_ABSENT, |value| {
                    protocol_tag(value.kind)
                }),
            point_key: borrow_bytes(sample.point_key.as_bytes()),
            value,
            source_quality: NgSampleSourceQuality::borrow(&sample.source_quality),
            clock_quality: NgSampleClockQuality::borrow(sample.time_quality.as_ref()),
            origin: NgSampleOrigin::borrow(&sample.origin),
            source_time: sample.source_time.into(),
            protocol_time: protocol_time.map(|value| value.time).into(),
            received_time: sample.received_time.into(),
            state_changed_at: Some(sample.state_changed_at).into(),
        })
    }

    /// Copy one original sample into an admitted local owner.
    ///
    /// # Safety
    /// The caller retains all borrowed fields for the entire synchronous copy.
    pub unsafe fn receive(
        &self,
        original: &ByteBudget,
    ) -> Result<BackingOwner<PointSample, ByteLease>, u32> {
        let mut credit = ByteLease::new(original.clone());
        // SAFETY: All borrowed fields are live until this copy returns.
        let sample = unsafe { self.receive_into(&mut credit) }?;
        Ok(BackingOwner::new(sample, credit))
    }

    /// Add one validated sample to a batch's existing receiving responsibility.
    ///
    /// # Safety
    /// The caller retains all borrowed fields for the entire synchronous copy.
    pub unsafe fn receive_into(&self, credit: &mut ByteLease) -> Result<PointSample, u32> {
        let mut pending = ByteLease::new(credit.budget().clone());
        let limit = pending.budget().limit();
        // SAFETY: The source remains borrowed through this synchronous copy.
        let point = unsafe { self.copy_with(limit, None, &mut |bytes| pending.grow(bytes)) }?;
        if !credit.merge(&mut pending) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(point)
    }

    /// Copy one sample using the caller's unpublished receiving charge.
    /// An exact registered key shares the receiver's existing backing. Other payloads use new credit.
    /// The caller releases staged credit if decoding fails.
    ///
    /// # Safety
    /// Every original field remains live through this synchronous copy.
    pub unsafe fn copy_with(
        &self,
        limit: usize,
        registered_key: Option<&Arc<str>>,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<PointSample, u32> {
        let protocol_time = copy_protocol_time(self.protocol_time_kind, self.protocol_time)?;
        // SAFETY: The synchronous source lends all dynamic fields until this copy returns.
        let point = unsafe {
            let value = copy_optional_value(&self.value, limit, reserve)?;
            PointSample {
                point_id: self.point_id,
                point_key: copy_text(self.point_key, limit, registered_key, reserve)?,
                value_type: value.as_ref().map(|value| value.data_type()),
                value,
                source_quality: self.source_quality.copy(limit, reserve)?,
                freshness: freshness(self.freshness)?,
                source_time: self.source_time.try_into()?,
                source_time_status: source_time_status(self.source_time_status)?,
                time_quality: self.clock_quality.copy(limit, reserve)?,
                protocol_time,
                received_time: self.received_time.try_into()?,
                state_changed_at: Option::<DateTime<Utc>>::try_from(self.state_changed_at)?
                    .ok_or(NG_STATUS_INVALID_BUFFER)?,
                origin: self.origin.copy(limit, reserve)?,
                update_kind: update(self.update_kind)?,
                retained_backing: RetainedBacking::default(),
            }
        };
        point
            .validate_time()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        Ok(point)
    }
}

impl NgPointPatch {
    /// Lend one partial observation including the producer's exact evidence presence.
    pub fn borrow(patch: &PointPatch) -> Self {
        let (source_time_kind, source_time_status, source_time, clock_quality) =
            match &patch.source_time {
                Some(SourceTimeUpdate::Provided(value)) => (
                    abi::NG_PATCH_TIME_PROVIDED,
                    abi::NG_SAMPLE_TIME_PROVIDED,
                    Some(value.time).into(),
                    NgSampleClockQuality::borrow(value.quality.as_ref()),
                ),
                Some(SourceTimeUpdate::Unavailable(status)) => (
                    abi::NG_PATCH_TIME_UNAVAILABLE,
                    source_time_tag(*status),
                    NgSampleUtc::default(),
                    NgSampleClockQuality::borrow(None),
                ),
                None => (
                    abi::NG_PATCH_TIME_UNCHANGED,
                    abi::NG_SAMPLE_TIME_NOT_OBSERVED,
                    NgSampleUtc::default(),
                    NgSampleClockQuality::borrow(None),
                ),
            };
        let (flags, source_quality) = patch.source_quality.as_ref().map_or_else(
            || (0, NgSampleSourceQuality::borrow(&SourceQuality::default())),
            |quality| {
                (
                    abi::NG_PATCH_SOURCE_QUALITY,
                    NgSampleSourceQuality::borrow(quality),
                )
            },
        );
        let protocol_time = patch.protocol_time;
        Self {
            device_id: patch.device_id,
            point_id: patch.point_id,
            point_key: borrow_bytes(patch.point_key.as_bytes()),
            value: borrow_optional_value(patch.value.as_ref()),
            source_quality,
            clock_quality,
            origin: NgSampleOrigin::borrow(&patch.origin),
            source_time,
            protocol_time: protocol_time.map(|value| value.time).into(),
            received_time: Some(patch.received_time).into(),
            flags,
            source_time_kind,
            source_time_status,
            protocol_time_kind: protocol_time
                .map_or(abi::NG_SAMPLE_PROTOCOL_TIME_ABSENT, |value| {
                    protocol_tag(value.kind)
                }),
            reserved: 0,
        }
    }

    /// Add one validated patch to the existing batch's receiving responsibility.
    ///
    /// # Safety
    /// The original source leaves all of this record's borrowed fields live through the copy.
    pub unsafe fn receive_into(&self, credit: &mut ByteLease) -> Result<PointPatch, u32> {
        let mut pending = ByteLease::new(credit.budget().clone());
        let limit = pending.budget().limit();
        // SAFETY: The source remains borrowed through this synchronous copy.
        let patch = unsafe { self.copy_with(limit, &mut |bytes| pending.grow(bytes)) }?;
        if !credit.merge(&mut pending) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(patch)
    }

    /// Copy one patch using the caller's unpublished receiving charge.
    /// The caller releases staged credit if decoding fails.
    ///
    /// # Safety
    /// Every original field remains live through this synchronous copy.
    pub unsafe fn copy_with(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<PointPatch, u32> {
        if self.flags & !abi::NG_PATCH_SOURCE_QUALITY != 0 || self.reserved != 0 {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let protocol_time = copy_protocol_time(self.protocol_time_kind, self.protocol_time)?;
        // SAFETY: The original source fields remain borrowed through this entire conversion.
        let patch = unsafe {
            let source_quality = if self.flags == abi::NG_PATCH_SOURCE_QUALITY {
                Some(self.source_quality.copy(limit, reserve)?)
            } else if self.source_quality.is_absent() {
                None
            } else {
                return Err(NG_STATUS_INVALID_BUFFER);
            };
            let clock_quality = self.clock_quality.copy(limit, reserve)?;
            let source_time = Option::<DateTime<Utc>>::try_from(self.source_time)?;
            let source_time = match (self.source_time_kind, source_time, clock_quality) {
                (abi::NG_PATCH_TIME_UNCHANGED, None, None)
                    if self.source_time_status == abi::NG_SAMPLE_TIME_NOT_OBSERVED =>
                {
                    None
                }
                (abi::NG_PATCH_TIME_UNAVAILABLE, None, None) => Some(
                    SourceTimeUpdate::Unavailable(source_time_status(self.source_time_status)?),
                ),
                (abi::NG_PATCH_TIME_PROVIDED, Some(time), quality)
                    if self.source_time_status == abi::NG_SAMPLE_TIME_PROVIDED =>
                {
                    Some(SourceTimeUpdate::Provided(SourceTimestamp {
                        time,
                        quality,
                    }))
                }
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            PointPatch {
                device_id: self.device_id,
                point_id: self.point_id,
                point_key: copy_text(self.point_key, limit, None, reserve)?,
                value: copy_optional_value(&self.value, limit, reserve)?,
                source_quality,
                source_time,
                protocol_time,
                received_time: Option::<DateTime<Utc>>::try_from(self.received_time)?
                    .ok_or(NG_STATUS_INVALID_BUFFER)?,
                origin: self.origin.copy(limit, reserve)?,
            }
        };
        Ok(patch)
    }
}

fn borrow_optional_value(value: Option<&NGValue>) -> NgScalarValue {
    value.map_or_else(
        || NgScalarValue {
            data_type: abi::NG_SAMPLE_NO_VALUE,
            reserved: [0; 6],
            inline_bytes: [0; 16],
            dynamic: NgByteSlice::absent(),
        },
        NgScalarValue::borrow,
    )
}

/// # Safety
/// The original caller owns the dynamic scalar field through this copy.
unsafe fn copy_optional_value(
    raw: &NgScalarValue,
    limit: usize,
    reserve: &mut impl FnMut(usize) -> bool,
) -> Result<Option<NGValue>, u32> {
    if raw.data_type == abi::NG_SAMPLE_NO_VALUE {
        if raw.reserved != [0; 6] || raw.inline_bytes != [0; 16] || !raw.dynamic.is_absent() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(None)
    } else {
        // SAFETY: The original peer retains the complete borrowed dynamic field.
        unsafe { raw.copy_with(limit, reserve) }.map(Some)
    }
}

fn copy_protocol_time(tag: u8, raw: NgSampleUtc) -> Result<Option<ProtocolTimestamp>, u32> {
    match Option::<DateTime<Utc>>::try_from(raw)? {
        Some(time) => Ok(Some(ProtocolTimestamp {
            kind: protocol_kind(tag)?,
            time,
        })),
        None if tag == abi::NG_SAMPLE_PROTOCOL_TIME_ABSENT => Ok(None),
        None => Err(NG_STATUS_INVALID_BUFFER),
    }
}

impl From<Option<DateTime<Utc>>> for NgSampleUtc {
    fn from(value: Option<DateTime<Utc>>) -> Self {
        value.map_or_else(Self::default, |value| Self {
            unix_seconds: value.timestamp(),
            nanoseconds: value.timestamp_subsec_nanos(),
            present: 1,
        })
    }
}

impl TryFrom<NgSampleUtc> for Option<DateTime<Utc>> {
    type Error = u32;

    fn try_from(raw: NgSampleUtc) -> Result<Self, Self::Error> {
        match raw.present {
            0 if raw.unix_seconds == 0 && raw.nanoseconds == 0 => Ok(None),
            1 => DateTime::from_timestamp(raw.unix_seconds, raw.nanoseconds)
                .map(Some)
                .ok_or(NG_STATUS_INVALID_BUFFER),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

impl NgSampleRawQuality {
    fn borrow(value: Option<&RawQuality>) -> Self {
        let Some(value) = value else {
            return Self {
                protocol: NgByteSlice::absent(),
                bytes: NgByteSlice::absent(),
                bit_len: 0,
                reserved: [0; 6],
            };
        };
        Self {
            protocol: borrow_bytes(value.protocol.as_bytes()),
            bytes: borrow_bytes(&value.bytes),
            bit_len: value.bit_len,
            reserved: [0; 6],
        }
    }

    fn is_absent(&self) -> bool {
        self.protocol.is_absent()
            && self.bytes.is_absent()
            && self.bit_len == 0
            && self.reserved == [0; 6]
    }

    /// # Safety
    /// The original owner lends both byte ranges through this copy.
    unsafe fn copy(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<Option<RawQuality>, u32> {
        if self.is_absent() {
            return Ok(None);
        }
        if self.reserved != [0; 6] {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: Both original fields remain live through the copy.
        let (protocol, bytes) = unsafe {
            let protocol = copy_text(self.protocol, limit, None, reserve)?;
            let bytes = borrowed(self.bytes, limit)?;
            arc_charge(bytes.len(), reserve)?;
            (protocol, Arc::from(bytes))
        };
        Ok(Some(RawQuality {
            protocol,
            bytes,
            bit_len: self.bit_len,
        }))
    }
}

impl NgSampleSourceQuality {
    fn borrow(quality: &SourceQuality) -> Self {
        Self {
            raw: NgSampleRawQuality::borrow(quality.raw.as_ref()),
            validity: quality_tag(quality.validity),
            test: bool_tag(quality.test),
            reserved: [0; 6],
        }
    }

    fn is_absent(&self) -> bool {
        self.validity == 0 && self.test == 0 && self.reserved == [0; 6] && self.raw.is_absent()
    }

    /// # Safety
    /// The original source retains its raw evidence throughout this copy.
    unsafe fn copy(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<SourceQuality, u32> {
        if self.reserved != [0; 6] {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(SourceQuality {
            validity: quality(self.validity)?,
            test: optional_bool(self.test)?,
            // SAFETY: The original peer retains the full quality evidence through the call.
            raw: unsafe { self.raw.copy(limit, reserve) }?,
        })
    }
}

impl NgSampleClockQuality {
    fn borrow(value: Option<&TimeQuality>) -> Self {
        let Some(value) = value else {
            return Self {
                raw: NgSampleRawQuality::borrow(None),
                flags: 0,
                validity: 0,
                clock_failure: 0,
                clock_not_synchronized: 0,
                leap_seconds_known: 0,
                summer_time: 0,
                substituted: 0,
                accuracy: 0,
            };
        };
        let mut flags = abi::NG_SAMPLE_CLOCK_PRESENT;
        if value.accuracy.is_some() {
            flags |= abi::NG_SAMPLE_CLOCK_ACCURACY;
        }
        Self {
            raw: NgSampleRawQuality::borrow(value.raw.as_ref()),
            flags,
            validity: quality_tag(value.validity),
            clock_failure: bool_tag(value.clock_failure),
            clock_not_synchronized: bool_tag(value.clock_not_synchronized),
            leap_seconds_known: bool_tag(value.leap_seconds_known),
            summer_time: bool_tag(value.summer_time),
            substituted: bool_tag(value.substituted),
            accuracy: value.accuracy.unwrap_or(0),
        }
    }

    /// # Safety
    /// The caller retains every borrowed original clock-quality field.
    unsafe fn copy(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<Option<TimeQuality>, u32> {
        let has_accuracy = self.flags & abi::NG_SAMPLE_CLOCK_ACCURACY != 0;
        if self.flags & !(abi::NG_SAMPLE_CLOCK_PRESENT | abi::NG_SAMPLE_CLOCK_ACCURACY) != 0
            || (!has_accuracy && self.accuracy != 0)
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if self.flags & abi::NG_SAMPLE_CLOCK_PRESENT == 0 {
            let absent = !has_accuracy
                && self.raw.is_absent()
                && [
                    self.validity,
                    self.clock_failure,
                    self.clock_not_synchronized,
                    self.leap_seconds_known,
                    self.summer_time,
                    self.substituted,
                    self.accuracy,
                ] == [0; 7];
            return if absent {
                Ok(None)
            } else {
                Err(NG_STATUS_INVALID_BUFFER)
            };
        }
        Ok(Some(TimeQuality {
            validity: quality(self.validity)?,
            clock_failure: optional_bool(self.clock_failure)?,
            clock_not_synchronized: optional_bool(self.clock_not_synchronized)?,
            leap_seconds_known: optional_bool(self.leap_seconds_known)?,
            summer_time: optional_bool(self.summer_time)?,
            substituted: optional_bool(self.substituted)?,
            accuracy: has_accuracy.then_some(self.accuracy),
            // SAFETY: This clock-quality sample owns every borrowed field through the call.
            raw: unsafe { self.raw.copy(limit, reserve) }?,
        }))
    }
}

impl NgSampleOrigin {
    fn borrow(value: &SampleOrigin) -> Self {
        let mut flags = 0;
        let mut epoch = |value: Option<u64>, flag| {
            value.map_or(0, |epoch| {
                flags |= flag;
                epoch
            })
        };
        Self {
            source_id: value
                .source_id
                .as_ref()
                .map_or_else(NgByteSlice::absent, |source| {
                    borrow_bytes(source.as_bytes())
                }),
            config_epoch: epoch(
                value.config_epoch.map(ConfigEpoch::get),
                abi::NG_SAMPLE_ORIGIN_CONFIG,
            ),
            session_epoch: epoch(
                value.session_epoch.map(SessionEpoch::get),
                abi::NG_SAMPLE_ORIGIN_SESSION,
            ),
            source_epoch: epoch(value.source_epoch, abi::NG_SAMPLE_ORIGIN_SOURCE),
            flags,
            reserved: 0,
        }
    }

    /// # Safety
    /// The complete original source identity remains borrowed until return.
    unsafe fn copy(
        &self,
        limit: usize,
        reserve: &mut impl FnMut(usize) -> bool,
    ) -> Result<SampleOrigin, u32> {
        if self.reserved != 0
            || self.flags
                & !(abi::NG_SAMPLE_ORIGIN_CONFIG
                    | abi::NG_SAMPLE_ORIGIN_SESSION
                    | abi::NG_SAMPLE_ORIGIN_SOURCE)
                != 0
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let epoch = |value, flag| {
            if self.flags & flag != 0 {
                Ok(Some(value))
            } else if value == 0 {
                Ok(None)
            } else {
                Err(NG_STATUS_INVALID_BUFFER)
            }
        };
        let config_epoch = epoch(self.config_epoch, abi::NG_SAMPLE_ORIGIN_CONFIG)?
            .map(|n| ConfigEpoch::from_raw(n).ok_or(NG_STATUS_INVALID_BUFFER))
            .transpose()?;
        let session_epoch = epoch(self.session_epoch, abi::NG_SAMPLE_ORIGIN_SESSION)?
            .map(|n| SessionEpoch::from_raw(n).ok_or(NG_STATUS_INVALID_BUFFER))
            .transpose()?;
        let source_epoch = epoch(self.source_epoch, abi::NG_SAMPLE_ORIGIN_SOURCE)?;
        let source_id = if self.source_id.is_absent() {
            None
        } else {
            // SAFETY: This exact original source slice remains live during transfer.
            Some(unsafe { copy_text(self.source_id, limit, None, reserve) }?)
        };
        Ok(SampleOrigin {
            source_id,
            config_epoch,
            session_epoch,
            source_epoch,
        })
    }
}

fn borrow_bytes(bytes: &[u8]) -> NgByteSlice {
    NgByteSlice {
        data: bytes.as_ptr(),
        len: bytes.len() as u64,
    }
}

fn bool_tag(value: Option<bool>) -> u8 {
    match value {
        None => abi::NG_SAMPLE_OPTION_UNKNOWN,
        Some(false) => abi::NG_SAMPLE_OPTION_FALSE,
        Some(true) => abi::NG_SAMPLE_OPTION_TRUE,
    }
}

fn optional_bool(tag: u8) -> Result<Option<bool>, u32> {
    match tag {
        abi::NG_SAMPLE_OPTION_UNKNOWN => Ok(None),
        abi::NG_SAMPLE_OPTION_FALSE => Ok(Some(false)),
        abi::NG_SAMPLE_OPTION_TRUE => Ok(Some(true)),
        _ => Err(NG_STATUS_INVALID_BUFFER),
    }
}

fn arc_charge(length: usize, reserve: &mut impl FnMut(usize) -> bool) -> Result<(), u32> {
    let bytes = Layout::array::<u8>(length).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let layout = Layout::new::<[usize; 2]>()
        .extend(bytes)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .0
        .pad_to_align();
    if !reserve(layout.size()) {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    Ok(())
}

/// # Safety
/// The caller holds the complete original byte range for the returned borrow.
unsafe fn borrowed<'a>(raw: NgByteSlice, limit: usize) -> Result<&'a [u8], u32> {
    let count = usize::try_from(raw.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if raw.data.is_null() || count > isize::MAX as usize {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    if count > limit {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    // SAFETY: The original owner keeps the byte field live for this synchronous transfer.
    Ok(unsafe { slice::from_raw_parts(raw.data, count) })
}

/// # Safety
/// The complete UTF-8 range remains borrowed through this copy.
unsafe fn copy_text(
    raw: NgByteSlice,
    limit: usize,
    registered: Option<&Arc<str>>,
    reserve: &mut impl FnMut(usize) -> bool,
) -> Result<Arc<str>, u32> {
    // SAFETY: The original caller guarantees this exact byte range through the copy.
    let bytes = unsafe { borrowed(raw, limit) }?;
    if let Some(key) = registered {
        // Compare the borrowed bytes before sharing the receiving host's existing allocation.
        if key.as_bytes() == bytes {
            return Ok(Arc::clone(key));
        }
    }
    let text = str::from_utf8(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    arc_charge(text.len(), reserve)?;
    Ok(Arc::from(text))
}
