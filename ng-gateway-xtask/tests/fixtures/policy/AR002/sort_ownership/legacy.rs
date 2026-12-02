use ng_gateway_domain::domain::common::SortOrder;

pub fn database_order() -> sea_orm::Order {
    SortOrder::Asc.into_sea_order()
}
