/// The fixture type opts into a native marker contract.
pub unsafe trait NativeContract {}

pub struct NativeItem;

unsafe impl NativeContract for NativeItem {}

pub type Callback = unsafe extern "C" fn(u8) -> u8;

extern "C" {
    pub fn foundation_original_foreign_symbol();
}

unsafe extern "C" {
    pub unsafe static FOUNDATION_READ_ONLY_NATIVE_FIXTURE: u32;
}

pub static mut COUNT: u32 = 0;

/// The caller must uphold the fixture's native function contract.
pub unsafe fn native_value() -> u8 {
    let value = 3u8;
    unsafe { std::ptr::read(&value) }
}

#[cfg_attr(all(), unsafe(no_mangle))]
pub extern "C" fn foundation_audited_export_fixture() -> u32 {
    3
}
