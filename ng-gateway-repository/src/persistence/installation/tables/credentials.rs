use super::{
    super::catalog::{InitContext, NGInitializer},
    pk_auto,
};
use ng_gateway_macros::UnseedableInitializer;
use sea_orm::{sea_query::*, DatabaseBackend, DeriveIden};

#[derive(DeriveIden, UnseedableInitializer)]
#[unseedable(meta(
    order = super::INIT_CREDENTIALS_ORDER,
    create_table = create_credentials_table
))]
pub enum Credentials {
    Table,
    Id,
    AccessToken,
    Type,
    Certificate,
    ClientId,
    Username,
    Password,
}

/// Default credential kind stored by the original SQLite catalog.
const BASIC_CREDENTIAL_KIND: i16 = 0;

fn create_credentials_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Credentials::Table)
        .col(pk_auto(Credentials::Id))
        .col(
            ColumnDef::new(Credentials::Type)
                .small_integer()
                .default(BASIC_CREDENTIAL_KIND)
                .not_null()
                .comment("证书类型"),
        )
        .col(
            ColumnDef::new(Credentials::AccessToken)
                .string_len(255)
                .not_null()
                .comment("访问令牌"),
        )
        .col(
            ColumnDef::new(Credentials::Certificate)
                .string()
                .comment("证书"),
        )
        .col(
            ColumnDef::new(Credentials::ClientId)
                .string_len(255)
                .comment("客户端ID"),
        )
        .col(
            ColumnDef::new(Credentials::Username)
                .string_len(255)
                .comment("用户名"),
        )
        .col(
            ColumnDef::new(Credentials::Password)
                .string_len(255)
                .comment("密码"),
        )
        .to_owned()
}
