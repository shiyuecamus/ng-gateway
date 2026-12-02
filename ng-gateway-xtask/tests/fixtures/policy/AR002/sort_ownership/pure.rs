use ng_gateway_domain::domain::common::{SortOrder, SortParams};

pub fn sort_order() -> SortOrder {
    SortParams::default().order()
}
