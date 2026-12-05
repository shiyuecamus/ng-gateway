//! A native transport reports bytes to its original channel counters.

use super::{
    abi::{
        NgHostTransportMeter, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_TRANSPORT_BYTES_IN,
        NG_TRANSPORT_BYTES_OUT,
    },
    operation::Retained,
};
use crate::southward::transport::SouthwardTransportMeter;
use std::{
    ffi::c_void,
    fmt::{Debug, Formatter, Result as FmtResult},
};

type Add = unsafe extern "C" fn(*mut c_void, u32, u64) -> u32;

/// The native transport keeps its installed channel meter alive through the last I/O.
pub struct NativeTransportMeter {
    owner: Retained,
    add: Add,
}

impl NativeTransportMeter {
    /// Retain the original metric owner for the life of this native meter.
    ///
    /// # Safety
    /// The callbacks come from the original channel and are callable through its retained owner.
    pub unsafe fn from_abi(raw: NgHostTransportMeter) -> Result<Self, u32> {
        let add = raw.add.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The installing host keeps the original owner published through this retain.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self { owner, add })
    }

    fn record(&self, direction: u32, bytes: u64) {
        // SAFETY: This native meter retains the same installed owner throughout the callback.
        let status = unsafe { (self.add)(self.owner.context(), direction, bytes) };
        if status != NG_STATUS_OK {
            tracing::debug!(status, direction, "host transport meter refused report");
        }
    }
}

impl Debug for NativeTransportMeter {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("NativeTransportMeter")
            .finish_non_exhaustive()
    }
}

impl SouthwardTransportMeter for NativeTransportMeter {
    fn add_bytes_in(&self, bytes: u64) {
        self.record(NG_TRANSPORT_BYTES_IN, bytes);
    }

    fn add_bytes_out(&self, bytes: u64) {
        self.record(NG_TRANSPORT_BYTES_OUT, bytes);
    }
}
