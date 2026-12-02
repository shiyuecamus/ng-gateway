use self::{ordinary::Limit, strict::Limit as StrictLimit};

mod ordinary {
    pub struct Limit;
}

mod strict {
    pub struct Limit;
}

pub fn independent() -> (Limit, StrictLimit) {
    (Limit, StrictLimit)
}
