use super::{
    super::catalog::{InitContext, NGInitializer},
    pk_auto,
};
use crate::persistence::integer_enum::Status;
use ng_gateway_macros::UnseedableInitializer;
use sea_orm::{sea_query::*, DatabaseBackend, DeriveIden};

#[derive(DeriveIden, UnseedableInitializer)]
#[unseedable(meta(
    order = super::INIT_APP_ORDER,
    create_table = create_app_table,
    create_indexes = create_app_indexes,
))]
pub enum App {
    Table,
    Id,
    PluginId,
    Name,
    Description,
    Config,
    RetryPolicy,
    QueuePolicy,
    Status,
    CreatedAt,
    UpdatedAt,
    DesiredRevision,
    AppliedRevision,
    ConfigurationState,
    ActivationError,
    ConfigurationUpdatedAt,
}

fn create_app_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(App::Table)
        .col(pk_auto(App::Id))
        .col(
            ColumnDef::new(App::PluginId)
                .integer()
                .not_null()
                .comment("FK: plugin.id"),
        )
        .col(
            ColumnDef::new(App::Name)
                .string_len(64)
                .not_null()
                .comment("Northward app name"),
        )
        .col(
            ColumnDef::new(App::Description)
                .string_len(512)
                .comment("Northward app description"),
        )
        .col(
            ColumnDef::new(App::Config)
                .json_binary()
                .not_null()
                .comment("Adapter config JSON"),
        )
        .col(
            ColumnDef::new(App::RetryPolicy)
                .json_binary()
                .not_null()
                .comment("Retry policy JSON"),
        )
        .col(
            ColumnDef::new(App::QueuePolicy)
                .json_binary()
                .not_null()
                .comment("Batch policy JSON"),
        )
        .col(
            ColumnDef::new(App::Status)
                .small_integer()
                .default(Status::Enabled)
                .not_null()
                .comment("状态-0:正常 1:禁用"),
        )
        .col(
            ColumnDef::new(App::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("创建时间"),
        )
        .col(
            ColumnDef::new(App::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("更新时间"),
        )
        .col(
            ColumnDef::new(App::DesiredRevision)
                .big_integer()
                .not_null()
                .default(1)
                .check(Expr::col(App::DesiredRevision).gt(0)),
        )
        .col(
            ColumnDef::new(App::AppliedRevision).big_integer().check(
                Expr::col(App::AppliedRevision)
                    .is_null()
                    .or(Expr::col(App::AppliedRevision)
                        .gt(0)
                        .and(Expr::col(App::AppliedRevision).lte(Expr::col(App::DesiredRevision)))),
            ),
        )
        .col(
            ColumnDef::new(App::ConfigurationState)
                .string()
                .not_null()
                .default("pending")
                .check(Expr::col(App::ConfigurationState).is_in([
                    "pending",
                    "activating",
                    "active",
                    "disabled",
                    "failed",
                ])),
        )
        .col(
            ColumnDef::new(App::ActivationError).string().check(
                Expr::col(App::ActivationError)
                    .is_null()
                    .or(Expr::cust("length(CAST(activation_error AS BLOB)) <= 4096")),
            ),
        )
        .col(
            ColumnDef::new(App::ConfigurationUpdatedAt)
                .timestamp()
                .not_null()
                .default(Expr::current_timestamp()),
        )
        .to_owned()
}

fn create_app_indexes(_: DatabaseBackend) -> Option<Vec<IndexCreateStatement>> {
    Some(vec![Index::create()
        .name("idx_nw_app_plugin")
        .table(App::Table)
        .col(App::PluginId)
        .to_owned()])
}
