use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::{
    driver::{ActiveModel, Entity as DriverEntity},
    integer_enum::{OsType, SourceType},
};
use ng_gateway_domain::domain::driver::NewDriver;
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{sea_query::*, DatabaseBackend, DbErr, DeriveIden};

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = NewDriver,
    order = super::INIT_DRIVER_ORDER,
    create_table = create_driver_table,
    create_indexes = create_driver_indexes,
    seed_data = get_driver_seed_data,
))]
pub enum Driver {
    Table,
    Id,
    Name,
    Description,
    #[sea_orm(iden = "driver_type")]
    Kind,
    Source,
    Version,
    BootContract,
    SdkVersion,
    OsType,
    OsArch,
    Size,
    Path,
    Checksum,
    Metadata,
    CreatedAt,
    UpdatedAt,
}

fn create_driver_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Driver::Table)
        .col(pk_auto(Driver::Id))
        .col(
            ColumnDef::new(Driver::Name)
                .string_len(64)
                .not_null()
                .comment("Driver name"),
        )
        .col(
            ColumnDef::new(Driver::Kind)
                .string_len(64)
                .not_null()
                .comment("Driver type"),
        )
        .col(
            ColumnDef::new(Driver::Description)
                .string_len(512)
                .comment("Driver description"),
        )
        .col(
            ColumnDef::new(Driver::Source)
                .small_integer()
                .default(SourceType::BuiltIn)
                .not_null()
                .comment("Driver source: 0 BuiltIn, 1 Custom"),
        )
        .col(
            ColumnDef::new(Driver::Version)
                .string_len(32)
                .not_null()
                .comment("Version"),
        )
        .col(
            ColumnDef::new(Driver::BootContract)
                .string_len(16)
                .not_null()
                .check(Expr::col(Driver::BootContract).eq("boot"))
                .comment("Boot contract"),
        )
        .col(
            ColumnDef::new(Driver::SdkVersion)
                .string_len(32)
                .not_null()
                .comment("SDK version"),
        )
        .col(
            ColumnDef::new(Driver::OsType)
                .small_integer()
                .default(OsType::Linux)
                .not_null()
                .comment("OS type"),
        )
        .col(
            ColumnDef::new(Driver::OsArch)
                .small_integer()
                .not_null()
                .comment("OS arch"),
        )
        .col(
            ColumnDef::new(Driver::Size)
                .big_integer()
                .not_null()
                .comment("File size"),
        )
        .col(
            ColumnDef::new(Driver::Path)
                .string_len(512)
                .not_null()
                .comment("Local path"),
        )
        .col(
            ColumnDef::new(Driver::Checksum)
                .string_len(64)
                .not_null()
                .comment("Checksum"),
        )
        .col(
            ColumnDef::new(Driver::Metadata)
                .json_binary()
                .not_null()
                .comment("Metadata JSON"),
        )
        .col(
            ColumnDef::new(Driver::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("创建时间"),
        )
        .col(
            ColumnDef::new(Driver::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("更新时间"),
        )
        .to_owned()
}

fn create_driver_indexes(_: DatabaseBackend) -> Option<Vec<IndexCreateStatement>> {
    Some(vec![
        Index::create()
            .name("ux_driver_type_version_platform")
            .table(Driver::Table)
            .col(Driver::Kind)
            .col(Driver::Version)
            .col(Driver::OsType)
            .col(Driver::OsArch)
            .unique()
            .to_owned(),
        Index::create()
            .name("idx_driver_arch")
            .table(Driver::Table)
            .col(Driver::OsType)
            .col(Driver::OsArch)
            .to_owned(),
    ])
}

async fn get_driver_seed_data(_: &mut InitContext) -> Result<Option<Vec<NewDriver>>, DbErr> {
    Ok(None)
}

impl SeedableTrait for NewDriver {
    type ActiveModel = ActiveModel;
    type Entity = DriverEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, sea_orm::DbErr> {
        Ok(ActiveModel::from(self.clone()))
    }
}
