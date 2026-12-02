#![forbid(unsafe_code)]

macro_rules! generated_block {
    () => {
        unsafe { 7 }
    };
}

pub fn compile_kernel() -> u8 {
    generated_block!()
}
