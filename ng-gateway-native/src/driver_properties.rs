//! Retain common southward properties under the host's original allocation domain.

use crate::factory::FactoryError;
use ng_gateway_domain::json_bound::value_bound_from_slice;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{PreparedShared, Shared},
};
use ng_gateway_sdk::ffi::{
    abi::{
        NgDriverModelIdentity, NgDriverPropertiesReceiver, NgDriverPropertiesView, NgFactoryHandle,
        NgNativeObject, NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL, NG_OBJECT_DRIVER_DEVICE,
        NG_OBJECT_DRIVER_POINT, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT,
    },
    driver_properties::{Action, Channel, Device, Parameter, Point},
};
use std::{
    ffi::c_void,
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
};

pub(crate) type Project =
    unsafe extern "C" fn(NgFactoryHandle, NgNativeObject, u64, NgDriverPropertiesReceiver) -> u32;

/// Host-local data projected from the exact converted object.
#[derive(Debug)]
pub enum Properties {
    Channel(Channel),
    Device(Device),
    Point(Point),
    Action(Action),
}

impl Properties {
    fn identity(&self) -> NgDriverModelIdentity {
        let (id, parent_id) = match self {
            Self::Channel(value) => (value.id, value.driver_id),
            Self::Device(value) => (value.id, value.channel_id),
            Self::Point(value) => (value.id, value.device_id),
            Self::Action(value) => (value.id, value.device_id),
        };
        NgDriverModelIdentity { id, parent_id }
    }
}

/// Complete properties and their original receiving credit remain inseparable.
pub struct DriverProperties {
    value: Properties,
    _credit: ByteLease,
}

impl DriverProperties {
    pub fn value(&self) -> &Properties {
        &self.value
    }

    /// # Safety
    /// The factory and object are retained and were issued by the verified callback's image.
    pub(crate) unsafe fn read(
        original: &ByteBudget,
        project: Project,
        factory: NgFactoryHandle,
        object: NgNativeObject,
        identity: NgDriverModelIdentity,
        maximum: usize,
    ) -> Result<Shared<Self>, FactoryError> {
        // The shared owner includes the fixed enum and lease. Keep only the
        // variable backing on the data receipt once the temporary graph retires.
        let storage = PreparedShared::<Self>::try_new(original).map_err(FactoryError::Io)?;
        let mut reception = Reception {
            original,
            expected: identity,
            kind: object.kind,
            maximum,
            visited: false,
            failure: None,
            value: None,
        };
        // SAFETY: The issuing model, synchronous receiver, and factory stay owned through the visit.
        let status = unsafe {
            project(
                factory,
                object,
                maximum as u64,
                NgDriverPropertiesReceiver {
                    context: ptr::from_mut(&mut reception).cast(),
                    visit: Some(receive),
                },
            )
        };
        let status = reception.failure.unwrap_or(status);
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        storage
            .initialize(reception.value.ok_or(FactoryError::InvalidOutput)?)
            .map_err(FactoryError::Io)
    }
}

struct Reception<'a> {
    original: &'a ByteBudget,
    expected: NgDriverModelIdentity,
    kind: u32,
    maximum: usize,
    visited: bool,
    failure: Option<u32>,
    value: Option<DriverProperties>,
}

impl Reception<'_> {
    /// # Safety
    /// The issuing image lends the complete immutable property extent until this call returns.
    unsafe fn project(&self, view: &NgDriverPropertiesView) -> Result<DriverProperties, u32> {
        let length = usize::try_from(view.properties.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let count = usize::try_from(view.parameter_count).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if view.reserved != 0
            || view.kind != self.kind
            || view.identity != self.expected
            || length == 0
            || length > self.maximum
            || length > isize::MAX as usize
            || view.properties.data.is_null()
            || count > length
            || (count != 0 && view.kind != NG_OBJECT_DRIVER_ACTION)
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: The original image loans exactly this nonempty validated in-call extent.
        let bytes = unsafe { slice::from_raw_parts(view.properties.data, length) };
        let scratch = length
            .checked_mul(10)
            .and_then(|bytes| bytes.checked_add(4096))
            .and_then(|bytes| self.original.reserve(bytes))
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let graph = value_bound_from_slice(bytes, 0).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let parameters = if count == 0 {
            0
        } else {
            count
                .max(4)
                .checked_next_power_of_two()
                .and_then(|capacity| capacity.checked_mul(size_of::<Parameter>()))
                .ok_or(NG_STATUS_RESOURCE_LIMIT)?
        };
        let peak = parameters
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(graph.peak))
            .and_then(|bytes| bytes.checked_add(size_of::<Properties>()))
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let mut credit = self
            .original
            .reserve(peak)
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let value = match view.kind {
            NG_OBJECT_DRIVER_CHANNEL => serde_json::from_slice(bytes).map(Properties::Channel),
            NG_OBJECT_DRIVER_DEVICE => serde_json::from_slice(bytes).map(Properties::Device),
            NG_OBJECT_DRIVER_POINT => serde_json::from_slice(bytes).map(Properties::Point),
            NG_OBJECT_DRIVER_ACTION => serde_json::from_slice(bytes).map(Properties::Action),
            _ => return Err(NG_STATUS_INVALID_BUFFER),
        }
        .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        if value.identity() != self.expected
            || matches!(&value, Properties::Action(action) if action.inputs.len() != count)
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        drop(scratch);
        // Point properties decode into a fixed record with only these owned strings.
        // The JSON graph allowance is scratch capacity for this case.
        let retained = match &value {
            Properties::Point(point) => point
                .name
                .capacity()
                .checked_add(point.key.capacity())
                .and_then(|bytes| {
                    bytes.checked_add(point.unit.as_ref().map_or(0, String::capacity))
                }),
            _ => graph.retained.checked_add(parameters),
        }
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        if !credit.shrink_to(retained) {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        Ok(DriverProperties {
            value,
            _credit: credit,
        })
    }
}

unsafe extern "C" fn receive(context: *mut c_void, view: *const NgDriverPropertiesView) -> u32 {
    if context.is_null() || !context.cast::<Reception<'_>>().is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The dispatcher exclusively lends the initialized stack receiver for this invocation.
    let state = unsafe { &mut *context.cast::<Reception<'_>>() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if state.visited || view.is_null() || !view.is_aligned() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        state.visited = true;
        // SAFETY: The verified issuing image lends one complete projection and immutable contents.
        unsafe { state.project(&*view) }
    }))
    .unwrap_or(Err(NG_STATUS_PLUGIN_FAILURE));
    match result {
        Ok(value) => {
            state.value = Some(value);
            NG_STATUS_OK
        }
        Err(status) => {
            state.failure = Some(status);
            status
        }
    }
}
