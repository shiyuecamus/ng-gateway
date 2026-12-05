macro_rules! record_body {
    ($($constructor:ident)::+) => {{
        let record = $($constructor)::+ { payload: 17_u16 };
        match record {
            $($constructor)::+ { payload } => Some(payload),
            _ => None,
        }
    }};
}

macro_rules! record_input {
    ($($part:ident)::+) => { record_body!($($part)::+) };
}

pub mod negative;
pub mod positive;
