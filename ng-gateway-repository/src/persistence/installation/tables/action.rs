use super::{
    super::catalog::{InitContext, NGInitializer},
    pk_auto,
};
use ng_gateway_macros::UnseedableInitializer;
use sea_orm::{sea_query::*, DatabaseBackend, DeriveIden};

#[derive(DeriveIden, UnseedableInitializer)]
#[unseedable(meta(
    order = super::INIT_ACTION_ORDER,
    create_table = create_action_table,
    create_indexes = create_action_indexes,
))]
pub enum Action {
    Table,
    Id,
    DeviceId,
    Name,
    Command,
    Inputs,
    Target,
}

/// Create action table
fn create_action_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Action::Table)
        .col(pk_auto(Action::Id))
        .col(
            ColumnDef::new(Action::DeviceId)
                .integer()
                .not_null()
                .comment("Device ID"),
        )
        .col(
            ColumnDef::new(Action::Name)
                .string()
                .not_null()
                .comment("Action name"),
        )
        .col(
            ColumnDef::new(Action::Command)
                .string()
                .not_null()
                .comment("Command to execute"),
        )
        .col(
            ColumnDef::new(Action::Inputs)
                .json()
                .not_null()
                .comment("Input parameters JSON"),
        )
        .col(
            ColumnDef::new(Action::Target)
                .json()
                .not_null()
                .comment("Typed action-level operation"),
        )
        .to_owned()
}

/// Create action indexes for SQLite
fn create_action_indexes(_: DatabaseBackend) -> Option<Vec<IndexCreateStatement>> {
    Some(vec![
        Index::create()
            .name("idx_action_device_id")
            .table(Action::Table)
            .col(Action::DeviceId)
            .to_owned(),
        Index::create()
            .name("ux_action_device_command")
            .table(Action::Table)
            .col(Action::DeviceId)
            .col(Action::Command)
            .unique()
            .to_owned(),
    ])
}
