pub fn bytes() -> usize {
    use std::mem::size_of;
    let length = || {
        use std::mem::size_of_val;
        size_of_val(&true)
    };
    size_of::<u32>() + length()
}

pub fn from_nested_module() -> usize {
    mod local {
        use std::mem::size_of;

        pub fn bytes() -> usize {
            size_of::<u16>()
        }
    }
    local::bytes()
}

pub const WIDTH: usize = {
    use std::mem::size_of;
    size_of::<u128>()
};

pub async fn from_async_block() -> usize {
    async {
        use std::mem::size_of;
        size_of::<u16>()
    }
    .await
}

pub trait DefaultWidth {
    fn width(&self) -> usize {
        #[cfg(all())]
        use std::mem::size_of;
        size_of::<u32>()
    }
}
