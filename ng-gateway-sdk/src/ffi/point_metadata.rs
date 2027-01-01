//! Scoped point metadata with fixed fields and locally retained string backing.

use super::{
    abi::{
        NgByteSlice, NgHostPointMetadata, NgPointLookup, NgPointMetadata, NgPointReceiver,
        NG_POINT_BY_ID, NG_POINT_BY_PATH, NG_POINT_LIST, NG_POINT_MAX, NG_POINT_MIN,
        NG_POINT_NEGATE, NG_POINT_OFFSET, NG_POINT_SCALE, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
    operation::Retained,
};
use crate::{
    admission::ByteBudget,
    allocation::{Buffer, PreparedShared, Shared},
    northward::model::{MetadataText, PointMeta, PointSnapshot},
    southward::types::{AccessMode, DataPointType},
    transform::Transform,
};

use ng_gateway_models::value::{
    data_type::DataType,
    range::{NumericBound, TypedRange},
};
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
};

type Lookup = unsafe extern "C" fn(*mut c_void, NgPointLookup, NgPointReceiver) -> u32;
type Points = Buffer<PointSnapshot>;
const VALUE_FLAGS: u32 =
    NG_POINT_MIN | NG_POINT_MAX | NG_POINT_SCALE | NG_POINT_OFFSET | NG_POINT_NEGATE;

fn bytes(value: &str) -> NgByteSlice {
    NgByteSlice {
        data: value.as_ptr(),
        len: value.len() as u64,
    }
}

impl From<&PointMeta> for NgPointMetadata {
    /// Lend this metadata's immutable fields through the synchronous receiver.
    fn from(point: &PointMeta) -> Self {
        let mut flags = 0;
        let mut optional = |flag, value: Option<f64>| {
            value.map_or(0, |value| {
                flags |= flag;
                value.to_bits()
            })
        };
        let scale_bits = optional(NG_POINT_SCALE, point.transform.transform_scale);
        let offset_bits = optional(NG_POINT_OFFSET, point.transform.transform_offset);
        let mut bound = |flag, value: Option<NumericBound>| {
            value.map_or([0; 16], |v| {
                flags |= flag;
                v.native()
            })
        };
        let minimum = bound(NG_POINT_MIN, point.min_value);
        let maximum = bound(NG_POINT_MAX, point.max_value);
        if point.transform.transform_negate {
            flags |= NG_POINT_NEGATE;
        }
        Self {
            point_id: point.point_id,
            channel_id: point.channel_id,
            device_id: point.device_id,
            data_type: point.data_type as i16,
            point_type: point.point_type as i16,
            access_mode: point.access_mode as i16,
            logical_type: point
                .transform
                .transform_data_type
                .map_or(-1, |kind| kind as i16),
            flags,
            minimum,
            maximum,
            scale_bits,
            offset_bits,
            channel_name: bytes(&point.channel_name),
            device_name: bytes(&point.device_name),
            point_name: bytes(&point.point_name),
            point_key: bytes(&point.point_key),
            unit: point
                .unit
                .as_deref()
                .map_or_else(NgByteSlice::absent, bytes),
            description: point
                .description
                .as_deref()
                .map_or_else(NgByteSlice::absent, bytes),
        }
    }
}

/// Retained view of the client's current host authorization, evaluated on every lookup.
pub struct NativePointMetadata {
    owner: Retained,
    original: ByteBudget,
    lookup: Lookup,
}

impl NativePointMetadata {
    /// Retain this exact app-scoped provider.
    ///
    /// # Safety
    /// The trusted host keeps the original context and its synchronous byte borrows live.
    pub unsafe fn from_abi(raw: NgHostPointMetadata, original: &ByteBudget) -> Result<Self, u32> {
        let lookup = raw.lookup.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The provider remains published through this synchronous retain.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            original: original.clone(),
            lookup,
        })
    }

    /// Read only the point currently visible to this app.
    pub fn by_id(&self, point_id: i32) -> Result<Option<PointSnapshot>, u32> {
        let lookup = NgPointLookup {
            kind: NG_POINT_BY_ID,
            point_id,
            channel: NgByteSlice::absent(),
            device: NgByteSlice::absent(),
            point_key: NgByteSlice::absent(),
        };
        Ok(self.read_points(lookup)?.into_iter().next())
    }

    /// Resolve a current authorized point path from the original host index.
    pub fn by_path(
        &self,
        channel: &str,
        device: &str,
        point_key: &str,
    ) -> Result<Option<PointSnapshot>, u32> {
        let lookup = NgPointLookup {
            kind: NG_POINT_BY_PATH,
            point_id: 0,
            channel: bytes(channel),
            device: bytes(device),
            point_key: bytes(point_key),
        };
        Ok(self.read_points(lookup)?.into_iter().next())
    }

    /// Read one admitted snapshot of the current application scope.
    pub fn list(&self) -> Result<Points, u32> {
        self.read_points(NgPointLookup {
            kind: NG_POINT_LIST,
            point_id: 0,
            channel: NgByteSlice::absent(),
            device: NgByteSlice::absent(),
            point_key: NgByteSlice::absent(),
        })
    }

    /// No point or text allocation is retained on the comparison path. The
    /// provider still evaluates the application's current scope on every call.
    pub fn matches(&self, expected: &PointMeta) -> Result<bool, u32> {
        let query = NgPointLookup {
            kind: NG_POINT_BY_ID,
            point_id: expected.point_id,
            channel: NgByteSlice::absent(),
            device: NgByteSlice::absent(),
            point_key: NgByteSlice::absent(),
        };
        match self.query(query, Some(expected))? {
            Reply::Current(current) => Ok(current),
            Reply::Points(_) => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    fn read_points(&self, lookup: NgPointLookup) -> Result<Points, u32> {
        match self.query(lookup, None)? {
            Reply::Points(points) => Ok(points),
            Reply::Current(_) => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    fn query(&self, lookup: NgPointLookup, expected: Option<&PointMeta>) -> Result<Reply, u32> {
        let mut receipt = Receipt {
            original: &self.original,
            multiple: lookup.kind == NG_POINT_LIST,
            expected,
            result: None,
        };
        // SAFETY: The provider, query strings and receiver are live throughout the call.
        let status = unsafe {
            (self.lookup)(
                self.owner.context(),
                lookup,
                NgPointReceiver {
                    context: ptr::from_mut(&mut receipt).cast(),
                    receive: Some(receive),
                },
            )
        };
        match (status, receipt.result) {
            (NG_STATUS_OK, Some(result)) => result,
            (NG_STATUS_OK, None) => Err(NG_STATUS_INVALID_BUFFER),
            (code, _) => Err(code),
        }
    }
}

enum Reply {
    Points(Points),
    Current(bool),
}

struct Receipt<'a> {
    original: &'a ByteBudget,
    multiple: bool,
    expected: Option<&'a PointMeta>,
    result: Option<Result<Reply, u32>>,
}

unsafe extern "C" fn receive(
    context: *mut c_void,
    points: *const NgPointMetadata,
    count: u64,
) -> u32 {
    // SAFETY: The originating caller exclusively borrows its receipt through this lookup.
    let Some(receipt) = (unsafe { context.cast::<Receipt<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if receipt.result.is_some() {
        receipt.result = Some(Err(NG_STATUS_INVALID_BUFFER));
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let count = usize::try_from(count).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let extent = count
            .checked_mul(size_of::<NgPointMetadata>())
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        if (count > 1 && !receipt.multiple)
            || extent > isize::MAX as usize
            || (count != 0 && (points.is_null() || !points.is_aligned()))
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if count == 0 {
            return Ok(if receipt.expected.is_some() {
                Reply::Current(false)
            } else {
                Reply::Points(Buffer::default())
            });
        }
        // SAFETY: The verified host lends this immutable, contiguous registered batch.
        let raw = unsafe { slice::from_raw_parts(points, count) };
        if let Some(expected) = receipt.expected {
            // SAFETY: This is a single-row lookup. The host retains all byte ranges
            // for the complete comparison and no borrowed field leaves the call.
            return Ok(Reply::Current(unsafe { matches_point(&raw[0], expected) }));
        }
        let mut results = Buffer::try_with_capacity(receipt.original, count)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        for point in raw {
            // SAFETY: The host retains every borrowed field for this same C visit.
            let point = unsafe { copy_point(receipt.original, point) }?;
            results
                .try_push_with(|| PointSnapshot::Native(point))
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        Ok(Reply::Points(results))
    }))
    .unwrap_or(Err(NG_STATUS_PLUGIN_FAILURE));
    let status = result.as_ref().err().copied().unwrap_or(NG_STATUS_OK);
    receipt.result = Some(result);
    status
}

/// The verified host lends the row and all included UTF-8 byte ranges for
/// this call. Compare lengths and presence before dereferencing any text.
unsafe fn matches_point(raw: &NgPointMetadata, expected: &PointMeta) -> bool {
    let fields = NgPointMetadata::from(expected);
    let same = |data: NgByteSlice, value: Option<&str>| {
        let Some(value) = value else {
            return data.data.is_null() && data.len == 0;
        };
        if data.data.is_null() || data.len != value.len() as u64 {
            return false;
        }
        // SAFETY: The live host owns this complete immutable slice. Its length
        // equals an existing str length, and byte alignment is one.
        let bytes = unsafe { slice::from_raw_parts(data.data, value.len()) };
        bytes == value.as_bytes()
    };
    raw.point_id == fields.point_id
        && raw.device_id == fields.device_id
        && raw.channel_id == fields.channel_id
        && raw.data_type == fields.data_type
        && raw.point_type == fields.point_type
        && raw.access_mode == fields.access_mode
        && raw.logical_type == fields.logical_type
        && raw.flags == fields.flags
        && raw.minimum == fields.minimum
        && raw.maximum == fields.maximum
        && raw.scale_bits == fields.scale_bits
        && raw.offset_bits == fields.offset_bits
        && same(raw.channel_name, Some(expected.channel_name.as_ref()))
        && same(raw.device_name, Some(expected.device_name.as_ref()))
        && same(raw.point_name, Some(expected.point_name.as_ref()))
        && same(raw.point_key, Some(expected.point_key.as_ref()))
        && same(raw.unit, expected.unit.as_deref())
        && same(raw.description, expected.description.as_deref())
}

unsafe fn copy_point(
    original: &ByteBudget,
    raw: &NgPointMetadata,
) -> Result<Shared<PointMeta>, u32> {
    if raw.flags & !VALUE_FLAGS != 0 {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let data_type = DataType::try_from(raw.data_type).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let logical = match raw.logical_type {
        -1 => None,
        kind => Some(DataType::try_from(kind).map_err(|_| NG_STATUS_INVALID_BUFFER)?),
    };
    let point_type = match raw.point_type {
        0 => DataPointType::Attribute,
        1 => DataPointType::Telemetry,
        _ => return Err(NG_STATUS_INVALID_BUFFER),
    };
    let access_mode = match raw.access_mode {
        0 => AccessMode::Read,
        1 => AccessMode::Write,
        2 => AccessMode::ReadWrite,
        _ => return Err(NG_STATUS_INVALID_BUFFER),
    };
    let slot = PreparedShared::try_new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    // SAFETY: Every field remains within the issuing metadata batch's synchronous borrow.
    let required = |text| unsafe { copy_text(original, text) }.map(MetadataText::from);
    let optional = |text: NgByteSlice| {
        if text.data.is_null() && text.len == 0 {
            Ok(None)
        } else {
            required(text).map(Some)
        }
    };
    let value = |flag, bits| (raw.flags & flag != 0).then_some(f64::from_bits(bits));
    let ty = logical.unwrap_or(data_type);
    let bound = |flag, bytes| {
        if raw.flags & flag != 0 {
            NumericBound::from_native(ty, bytes)
                .map(Some)
                .map_err(|_| NG_STATUS_INVALID_BUFFER)
        } else if bytes == [0; 16] {
            Ok(None)
        } else {
            Err(NG_STATUS_INVALID_BUFFER)
        }
    };
    let min_value = bound(NG_POINT_MIN, raw.minimum)?;
    let max_value = bound(NG_POINT_MAX, raw.maximum)?;
    TypedRange::new(ty, min_value, max_value).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let point = PointMeta {
        point_id: raw.point_id,
        channel_id: raw.channel_id,
        device_id: raw.device_id,
        channel_name: required(raw.channel_name)?,
        device_name: required(raw.device_name)?,
        point_name: required(raw.point_name)?,
        point_key: required(raw.point_key)?,
        data_type,
        point_type,
        access_mode,
        unit: optional(raw.unit)?,
        min_value,
        max_value,
        transform: Transform {
            transform_data_type: logical,
            transform_scale: value(NG_POINT_SCALE, raw.scale_bits),
            transform_offset: value(NG_POINT_OFFSET, raw.offset_bits),
            transform_negate: raw.flags & NG_POINT_NEGATE != 0,
        },
        description: optional(raw.description)?,
    };
    slot.initialize(point).map_err(|_| NG_STATUS_RESOURCE_LIMIT)
}

unsafe fn copy_text(original: &ByteBudget, text: NgByteSlice) -> Result<Shared<str>, u32> {
    let length = usize::try_from(text.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    if text.data.is_null() || length > isize::MAX as usize || length > original.limit() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: The complete immutable text range is retained by the host for this callback.
    let bytes = unsafe { slice::from_raw_parts(text.data, length) };
    let copied = Shared::<[u8]>::try_from_slice(original, bytes)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .try_map(|bytes| str::from_utf8(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER))?;
    Ok(copied)
}
