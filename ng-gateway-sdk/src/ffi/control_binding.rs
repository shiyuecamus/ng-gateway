//! Project and receive exact physical control claims in either ABI direction.

use super::abi::{
    NgByteSlice, NgControlBindingView, NgPhysicalControlClaim, NG_CONTROL_CLAIM_OBJECT,
    NG_CONTROL_CLAIM_RANGE, NG_CONTROL_CLAIM_WHOLE, NG_CONTROL_REQUIRES_RELEASE,
    NG_CONTROL_REQUIRES_TERMINATION, NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER,
    NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_models::control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId};
use std::{alloc::Layout, ffi::c_void, mem::MaybeUninit, ptr, slice, str};
use uuid::Uuid;

impl NgControlBindingView {
    /// Lend this exact original binding during a synchronous native call.
    pub fn borrow(binding: &ControlBinding) -> Self {
        Self {
            authority_id: *Uuid::from(binding.authority_id).as_bytes(),
            flags: (u32::from(binding.requires_termination) * NG_CONTROL_REQUIRES_TERMINATION)
                | (u32::from(binding.requires_release) * NG_CONTROL_REQUIRES_RELEASE),
            reserved: 0,
            context: ptr::from_ref(binding).cast(),
            footprint_count: binding.footprints.len() as u64,
            footprint: Some(footprint),
        }
    }

    /// Receive the bounded complete claim set into the caller's original byte domain.
    ///
    /// # Safety
    /// The verified issuing side retains this immutable view and its exact callback during the read.
    pub unsafe fn receive(
        &self,
        max_footprints: usize,
        max_binding_bytes: usize,
        budget: &ByteBudget,
    ) -> Result<BackingOwner<ControlBinding, ByteLease>, u32> {
        let mut credit = ByteLease::new(budget.clone());
        // SAFETY: The caller retains this exact claim view through the synchronous copy.
        let binding =
            unsafe { self.copy_with(max_footprints, max_binding_bytes, |n| credit.grow(n)) }?;
        Ok(BackingOwner::new(binding, credit))
    }

    /// Copy the complete claim set using the caller's unpublished receiving charge.
    /// The caller releases staged credit if decoding fails.
    ///
    /// # Safety
    /// The original issuer retains this immutable view and callback through the copy.
    pub unsafe fn copy_with(
        &self,
        max_footprints: usize,
        max_binding_bytes: usize,
        mut reserve: impl FnMut(usize) -> bool,
    ) -> Result<ControlBinding, u32> {
        let allowed = NG_CONTROL_REQUIRES_TERMINATION | NG_CONTROL_REQUIRES_RELEASE;
        if self.reserved != 0 || self.flags & !allowed != 0 || self.context.is_null() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let authority_id = PhysicalAuthorityId::try_from(Uuid::from_bytes(self.authority_id))
            .map_err(|_| NG_STATUS_CONFIGURATION)?;
        let footprint = self.footprint.ok_or(NG_STATUS_INVALID_BUFFER)?;
        let count = usize::try_from(self.footprint_count).map_err(|_| NG_STATUS_CONFIGURATION)?;
        if !(1..=max_footprints).contains(&count) {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let encoded =
            Layout::array::<ControlFootprint>(count).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if !reserve(encoded.size()) {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        let mut footprints = Vec::new();
        footprints
            .try_reserve_exact(count)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if footprints.capacity() != count {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        let mut remaining = max_binding_bytes;
        for index in 0..self.footprint_count {
            let mut claim = MaybeUninit::<NgPhysicalControlClaim>::zeroed();
            // SAFETY: The issuer borrows our exclusive output in the original synchronous scope.
            let status = unsafe { footprint(self.context, index, claim.as_mut_ptr()) };
            if status != NG_STATUS_OK {
                return Err(status);
            }
            // SAFETY: This C record contains only zero-valid integers and pointer fields.
            let claim = unsafe { claim.assume_init() };
            if claim.reserved != 0 {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            let mut text = |raw| {
                // SAFETY: Every complete length-delimited source string is live during this visitor.
                unsafe { copy_text(raw, &mut remaining, &mut reserve) }
            };
            let footprint = match claim.kind {
                NG_CONTROL_CLAIM_OBJECT if claim.start == 0 && claim.end_exclusive == 0 => {
                    ControlFootprint::Object {
                        space: text(claim.space)?,
                        key: text(claim.key)?,
                    }
                }
                NG_CONTROL_CLAIM_RANGE if claim.key.is_absent() => ControlFootprint::Range {
                    space: text(claim.space)?,
                    start: claim.start,
                    end_exclusive: claim.end_exclusive,
                },
                NG_CONTROL_CLAIM_WHOLE
                    if claim.space.is_absent()
                        && claim.key.is_absent()
                        && claim.start == 0
                        && claim.end_exclusive == 0 =>
                {
                    ControlFootprint::WholeAuthority
                }
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            footprints.push(footprint);
        }
        let binding = ControlBinding {
            authority_id,
            footprints,
            requires_termination: self.flags & NG_CONTROL_REQUIRES_TERMINATION != 0,
            requires_release: self.flags & NG_CONTROL_REQUIRES_RELEASE != 0,
        };
        binding
            .validate(max_footprints, max_binding_bytes)
            .map_err(|_| NG_STATUS_CONFIGURATION)?;
        Ok(binding)
    }
}

unsafe extern "C" fn footprint(
    context: *const c_void,
    index: u64,
    output: *mut NgPhysicalControlClaim,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original resolver retains the exact binding inside this synchronous borrow.
    let Some(binding) = (unsafe { context.cast::<ControlBinding>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let claim = usize::try_from(index)
        .ok()
        .and_then(|index| binding.footprints.get(index));
    let (kind, space, key, start, end_exclusive) = match claim {
        Some(ControlFootprint::Object { space, key }) => {
            (NG_CONTROL_CLAIM_OBJECT, lend(space), lend(key), 0, 0)
        }
        Some(ControlFootprint::Range {
            space,
            start,
            end_exclusive,
        }) => (
            NG_CONTROL_CLAIM_RANGE,
            lend(space),
            NgByteSlice::absent(),
            *start,
            *end_exclusive,
        ),
        Some(ControlFootprint::WholeAuthority) => (
            NG_CONTROL_CLAIM_WHOLE,
            NgByteSlice::absent(),
            NgByteSlice::absent(),
            0,
            0,
        ),
        None => return NG_STATUS_INVALID_BUFFER,
    };
    // SAFETY: The visitor lends the complete output slot exclusively until this call returns.
    unsafe {
        output.write(NgPhysicalControlClaim {
            kind,
            reserved: 0,
            space,
            key,
            start,
            end_exclusive,
        })
    };
    NG_STATUS_OK
}

fn lend(value: &str) -> NgByteSlice {
    NgByteSlice {
        data: value.as_ptr(),
        len: value.len() as u64,
    }
}

/// # Safety
/// The source keeps the exact raw string live through this synchronous copy.
unsafe fn copy_text(
    raw: NgByteSlice,
    remaining: &mut usize,
    reserve: &mut impl FnMut(usize) -> bool,
) -> Result<String, u32> {
    let length = usize::try_from(raw.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if raw.data.is_null() || length == 0 || length > *remaining || length > isize::MAX as usize {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: The original issuer lends exactly this immutable byte extent.
    let source = unsafe { slice::from_raw_parts(raw.data, length) };
    let text = str::from_utf8(source).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if !reserve(length) {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    let mut result = String::new();
    result
        .try_reserve_exact(length)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    if result.capacity() != length {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    result.push_str(text);
    *remaining -= length;
    Ok(result)
}
