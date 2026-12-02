use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::{
    integer_enum::{RoleType, Status},
    role::{ActiveModel, Entity as RoleEntity},
};
use ng_gateway_domain::rbac::{SYSTEM_ADMIN_ROLE_CODE, SYSTEM_ADMIN_ROLE_NAME};
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{
    prelude::Json, sea_query::*, DatabaseBackend, DbErr, DeriveIden, DeriveIntoActiveModel,
    IntoActiveModel,
};

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = RoleSeed,
    order = super::INIT_ROLE_ORDER,
    create_table = create_role_table,
    seed_data = get_role_seed_data,
))]
pub enum Role {
    Table,
    Id,
    Name,
    Code,
    Sort,
    Type,
    Status,
    AdditionalInfo,
    CreatedAt,
    UpdatedAt,
}

fn create_role_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Role::Table)
        .col(pk_auto(Role::Id))
        .col(
            ColumnDef::new(Role::Name)
                .string_len(128)
                .not_null()
                .comment("名称"),
        )
        .col(
            ColumnDef::new(Role::Code)
                .string_len(50)
                .not_null()
                .comment("编码"),
        )
        .col(
            ColumnDef::new(Role::Sort)
                .integer()
                .default(0)
                .comment("排序"),
        )
        .col(
            ColumnDef::new(Role::Type)
                .small_integer()
                .default(RoleType::Custom)
                .not_null()
                .comment("类型"),
        )
        .col(
            ColumnDef::new(Role::Status)
                .small_integer()
                .default(Status::Enabled)
                .not_null()
                .comment("状态-0:正常 1:禁用"),
        )
        .col(
            ColumnDef::new(Role::AdditionalInfo)
                .json_binary()
                .comment("附加信息"),
        )
        .col(
            ColumnDef::new(Role::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("创建时间"),
        )
        .col(
            ColumnDef::new(Role::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("更新时间"),
        )
        .to_owned()
}

async fn get_role_seed_data(_: &mut InitContext) -> Result<Option<Vec<RoleSeed>>, DbErr> {
    let roles = vec![RoleSeed {
        id: 1,
        name: SYSTEM_ADMIN_ROLE_NAME.into(),
        code: SYSTEM_ADMIN_ROLE_CODE.into(),
        sort: Some(1),
        r#type: RoleType::BuiltIn,
        additional_info: None,
    }];
    Ok(Some(roles))
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel)]
pub(in crate::persistence::installation) struct RoleSeed {
    pub id: i32,
    pub name: String,
    pub code: String,
    pub sort: Option<i32>,
    pub r#type: RoleType,
    pub additional_info: Option<Json>,
}

impl SeedableTrait for RoleSeed {
    type ActiveModel = ActiveModel;
    type Entity = RoleEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, sea_orm::DbErr> {
        Ok(self.clone().into_active_model())
    }

    fn retain_seed(rows: Vec<Self>, context: &mut InitContext) {
        context.roles = Some(rows);
    }
}
