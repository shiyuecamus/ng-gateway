pub fn r#read_four_byte_value() -> usize {
    4
}

pub fn r#read_five_named_test_words() -> usize {
    5
}

pub struct Reader;

impl Reader {
    pub fn read_one_segment_for_a_case(&self) -> usize {
        6
    }
}

pub trait Source {
    fn read_http_payload_in_order(&self) -> usize;
}

unsafe extern "C" {
    pub fn register_current_device_state_at_startup();
}
